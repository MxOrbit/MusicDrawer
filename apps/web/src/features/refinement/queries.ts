import { useQuery } from '@tanstack/react-query';
import { useApi } from '../../api/ApiProvider';
import { orderCatalogs } from '../tagging/catalogs';

/** The metadata sources the server has configured. */
export function useCatalogs() {
  const api = useApi();
  return useQuery({
    queryKey: ['refinement', 'catalogs'],
    queryFn: ({ signal }) => api.listCatalogs(signal),
    select: orderCatalogs,
    retry: false,
  });
}
